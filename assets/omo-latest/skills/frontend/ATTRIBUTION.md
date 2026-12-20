# ATTRIBUTION / NOTICE

This package (`@oh-my-opencode/shared-skills`) includes third-party content that is
redistributed under its original license, consistent with the project's distribution
license (see `LICENSE.md`: "All third party components incorporated into the
oh-my-opencode Software are licensed under the original license provided by the owner of
the applicable component"). Each upstream's license and required notices are reproduced
below. Modifications to the original files are noted where applicable.

These third-party references are NOT committed to this repository. Each upstream is
tracked as a pinned git submodule under `packages/shared-skills/upstreams/<name>`, and the
build materializes the referenced files path-mapped into this skill's `references/` tree,
when packaging the published artifact. The file bodies are copied verbatim, except
materialized `SKILL.md` frontmatter may normalize an unquoted single-line `description:`
scalar into a JSON-quoted YAML string so Codex/OpenCode frontmatter parsing remains
deterministic; the description text itself is unchanged. The `Pinned upstream commit` line
in each section below records the exact submodule commit that the materialization reads.

Sections 5 and 6 are the exception: the files they cover are committed to this repository,
and their text and code are written afresh for this project rather than copied from the
upstream.

---

## 1. Open Design (brand and style design-system DESIGN.md references)

The brand and style design-system reference files under `frontend/references/design/<brand>.md`
(Apple, Stripe, Linear, Nike, BMW, Airbnb, Bugatti, Tesla, and the other named systems)
are path-mapped verbatim copies of the `design-systems/<brand>/DESIGN.md` files from the
Open Design project. They are not committed here; the build materializes them from the
pinned submodule under `packages/shared-skills/upstreams/open-design` into
`frontend/references/design/<brand>.md` (dots in `<brand>` map to dashes for the upstream
directory name, e.g. `linear.app` -> `linear-app`).

- Source: https://github.com/nexu-io/open-design
- Pinned upstream commit: cf58d3857424853f2307c92566c48cdd314c2c12
- Copyright 2026 Open Design contributors
- Licensed under the Apache License, Version 2.0 (the "License"); you may not use these
  files except in compliance with the License. You may obtain a copy of the License at:

      http://www.apache.org/licenses/LICENSE-2.0

  Unless required by applicable law or agreed to in writing, software distributed under
  the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
  KIND, either express or implied. See the License for the specific language governing
  permissions and limitations under the License. A full copy of the Apache-2.0 license
  text is provided in `LICENSE-Apache-2.0.txt` alongside this notice.

- **Changes (Apache-2.0 §4(b)):** the original `DESIGN.md` design-system files are
  redistributed verbatim. The only modification is path-mapping: each upstream
  `design-systems/<brand>/DESIGN.md` is renamed to `frontend/references/design/<brand>.md`
  (with dots in the brand name mapped to dashes for the upstream directory lookup). The
  file contents are byte-for-byte identical to the pinned upstream commit; no text is
  abridged, summarized, or rewritten.

- **Trademark notice:** All product names, brand names, trademarks, and registered
  trademarks referenced in these design-system files (e.g. Apple, BMW, Airbnb, Bugatti,
  Stripe, Nike, Tesla, and other named brands) are the property of their respective owners
  and are used for identification and descriptive purposes only. This project is not
  affiliated with, endorsed by, or sponsored by any of those brands. No trademark license
  is granted under the Apache License 2.0 (Section 6). Named typefaces are referenced by
  name only; no font binaries are included.

---

## 2. taste-skill (Leonxlnx) — taste design and copywriting skills

The taste-skill files under `frontend/references/design/` (`taste-skill.md` and
`taste-copywriting.md`) originate from the per-skill `SKILL.md` files of the MIT-licensed
taste-skill project (`skills/taste-skill/SKILL.md` -> `references/design/taste-skill.md`,
`skills/taste-copywriting/SKILL.md` -> `references/design/taste-copywriting.md`).
`taste-copywriting.md` is carried verbatim apart from frontmatter description quoting;
`taste-skill.md` is adapted for the mhc bundle to remove references to unshipped
external CLI scripts (`scripts/style.mjs`, `scripts/look.mjs`, `scripts/button.mjs`,
`scripts/gate.mjs`, `rates.mjs`, `sign.mjs`) and unshipped reference paths
(`references/kit.md`, `references/writing.md`), pointing instead to `taste-copywriting.md`
and the bundled `frontend` verification scripts under `scripts/perfection/` and
`scripts/detect/`.

- Source: https://github.com/Leonxlnx/taste-skill
- Official site: https://www.tasteskill.dev/
- Pinned upstream commit: bada7b70eb0c0f0d59ebfeac5c3022d54646b0eb

```
MIT License

Copyright (c) 2026 Leonxlnx

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

---

## 3. designpowers (Owl-Listener) — design operating-layer references

The designpowers reference corpus under `frontend/references/designpowers/vendor/` is
path-mapped from the designpowers project. It is not committed here; the build
materializes the selected files from the pinned submodule under
`packages/shared-skills/upstreams/designpowers`. The materialized set includes the
upstream `LICENSE`, ten `agents/*.md` role-reference files, and selected
`skills/*/SKILL.md` files renamed to `vendor/skills/*/reference.md` so they remain
reference documents instead of nested skill entrypoints. Bridge/state/router integration skills are intentionally
excluded; see `frontend/references/designpowers/UPSTREAM.md` for the allowlist and
exclusion list. Only the allowed frontmatter description quoting normalization described
above may alter these materialized `reference.md` files.

- Source: https://github.com/Owl-Listener/designpowers
- Pinned upstream commit: 3870170c68db654261d5d0aaafe9f18e1d68c149

```
MIT License

Copyright (c) 2026 MC Dean

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

---

## 4. Project-original files

`frontend/SKILL.md` (apart from three rules credited in section 5: the browser-drawn
surface rule, the type-and-spacing floor, and the generated-scaffold rule),
`frontend/references/design/README.md`, `_INDEX.md`, `aside.md`, `grounding.md`,
`design-system-architecture.md`, `dribbble.md`, `layout-skill.md`,
`print-paged-media.md`, `react-dev-tooling-skill.md`, `stylegallery.md`,
`frontend/references/perfection/README.md`, `react-perf-tooling.md`, and
`frontend/scripts/perfection/lighthouse-audit.py` are original to this project and require
no third-party attribution. The perfection docs and script only invoke third-party tools
(react-scan, react-doctor, react-grab, playwright-lighthouse, lighthouse, chrome-launcher)
at runtime; no source from those tools is vendored, so their licenses are not carried here.

`frontend/references/design/aside.md` is a project-original synthesis from live browser
capture evidence and a local reconnaissance run following the MIT-licensed
`JCodesMore/ai-website-cloner-template` workflow; it is not copied from Aside or from the
template. Aside names, trademarks, product text, and visual assets remain the property of
their respective owners and are referenced only for descriptive design-analysis purposes.

`frontend/references/design/dribbble.md` is a project-original operating guide for
visual-direction and craft research on Dribbble (dribbble.com); no Dribbble source,
documentation text, or shot artwork is vendored. Dribbble names and shot assets remain
the property of their respective owners, and the guide grants no license to copy, ship,
or commit reference imagery harvested through it.

`frontend/references/design/lazyweb.md` is a project-original, curl-only operating guide
for the Lazyweb (lazyweb.com) design-research API, written from live endpoint verification;
no Lazyweb source, documentation text, or screenshot content is vendored. Lazyweb names
remain the property of their owner, and the guide grants no license to ship, trace, or
commit reference screenshots harvested through it.

`frontend/references/design/interaction-skill.md` is a project-original, curl-only
operating guide for consulting the beui.dev animated-component registry during interaction
and motion work, written from live endpoint verification; no beui.dev source code,
documentation text, or component implementations are vendored. beui.dev names remain the
property of their owner, and the guide instructs reading component source for mechanism
extraction only, not copying it into references or projects.

`frontend/references/design/ambience-skill.md` is a project-original, curl-only operating
guide for consulting the react-bits (reactbits.dev) animated-component registry during hero
atmosphere, background, typographic-motion, and card-surface work, written from live endpoint
verification; no react-bits source code, documentation text, or component implementations are
vendored. react-bits is distributed under MIT plus the Commons Clause, which permits use inside
applications but forbids redistributing or porting the components themselves; the guide
therefore instructs reading component source for mechanism extraction only and never copying
it into references, design documents, or this repository. React Bits names remain the property
of their owner.

`frontend/references/design/component-catalogs.md` is a project-original, curl-only operating
guide that routes by tone and situation to public component catalogs (smoothui, cult-ui,
kokonutui, magicui, bklit, vengenceui, neobrutalism, daisyUI, shadcn/ui, animate-ui, Aceternity
UI, unlumen UI) and to the MUI X Charts styling docs, written from live endpoint, licence,
terms-of-service, and robots.txt verification on 2026-10-06; no catalog source code,
documentation text, or component implementations are vendored. It records each catalog's
licence class: animate-ui is MIT plus the Commons Clause, and Aceternity UI and unlumen UI
permit use in applications but forbid redistributing the components themselves, so the guide
instructs reading source for mechanism extraction only. It excludes styles.refero.design (its
robots.txt disallows AI agents), skiper-ui.com (its terms forbid copying site material), and
originkit.dev (partnership licence). All catalog names remain the property of their owners.

`frontend/references/design/clone-from-url.md` is a project-original runtime-extraction
workflow guide. Its browser + `getComputedStyle` clone approach and rule-based multi-viewport/state
fidelity guidance follow the MIT-licensed `JCodesMore/ai-website-cloner-template` (synced through
v0.6.1 / v0.6.2) clone-website workflow that `aside.md` cites; no source from that template is
copied. It carries no third-party attribution beyond that lineage note, and it grants no license
to copy any target site's trademarks, brand assets, or proprietary copy.

---

## 5. Impeccable (Paul Bakaus) - craft-floor rules

The craft floor in this skill (the minimum finish for browser-drawn surfaces, the type and
spacing thresholds, and the generated-scaffold patterns) builds on Impeccable's
craft-floor reference. Nothing here is a copy: the covered files are committed to this
repository and every sentence in them was written for this project.

- Source: https://github.com/pbakaus/impeccable
- Upstream file: `skill/reference/craft-floor.md`
- Pinned upstream commit: e27f603ee6259fd7a7bc1429b9006a1bb3f16bca
- Copyright 2025 Paul Bakaus
- Licence: Apache-2.0. The covered material may be used only under the terms of that
  licence, and it is provided without warranties or conditions of any kind, express or
  implied; read the licence for the exact permissions and limitations. The complete
  licence text ships next to this notice as `LICENSE-Apache-2.0.txt`.

Covered here:

- `frontend/references/perfection/craft-floor.md`;
- the three `frontend/SKILL.md` rules named in section 4;
- the `visual-qa/SKILL.md` checklist items A3 (its line-length part), A13, B8, E7, F8 and
  F9.

**Changes (Apache-2.0 §4(b)).**

- *Carried over from the source:* the list of browser-drawn surfaces; giving a heading more
  space above than below; the 65-75ch measure; the 6rem cap on display type; the -0.04em
  tracking floor; the scaffold and shadow patterns.
- *Added in this project:* a concrete CSS property for each surface; the 1.25x type step;
  the 1.5x above-to-below heading ratio; the 2x between-to-within group gap; a minimum
  measure on phones; the split between floors and defaults a route may override (the
  kicker is a removable default here, where the source forbids it outright); the mapping
  onto `/visual-qa` items.
- *Left out because it conflicts with this skill:* blur and `backdrop-filter` as a general
  motion material (allowed here only inside an ambience reveal the brief requested); one
  theme chosen per product category; decorative custom scrollbars; a blanket ban on
  bounce easing; a ban on common typefaces.
- The upstream `NOTICE.md` names only the MIT-licensed `platform-design-skills` project as
  the origin of its iOS and Android references. None of those references are used here.

---

## 6. Detect SDK - Impeccable detector and StyleGallery reflow

### Impeccable detector

Same upstream, commit and licence as section 5 (https://github.com/pbakaus/impeccable,
commit e27f603ee6259fd7a7bc1429b9006a1bb3f16bca, Copyright 2025 Paul Bakaus, Apache-2.0,
full text in `LICENSE-Apache-2.0.txt`).

Covered here:

- `frontend/scripts/detect/` - the SDK, its `rules/`, the CLI and the tests;
- `frontend/references/perfection/detect.md`;
- the development scripts `packages/shared-skills/scripts/detect-parity.ts`,
  `detect-source-parity.ts` and `detect-parity-oracle.ts`.

The SDK is a TypeScript reimplementation of the rule logic found in the upstream
`crates/core`, `crates/detect`, `crates/browser/src/hover_shift.rs` and
`crates/foundation/src/registry.rs`, including `hover-layout-shift`. No Rust or
JavaScript source was copied. So that findings stay comparable with the upstream detector,
this project reuses its waiver attribute `data-impeccable-ignore`, its rule ids, its
thresholds and its exemptions; the unit tests are modelled on the upstream fixtures.
`detect-parity-oracle.ts` does not ship. During development it extracts Impeccable's built
browser-side detector from a local clone in order to record baseline results; nothing from
that build is copied into this project.

**Changes (Apache-2.0 §4(b)).**

- A new TypeScript engine that runs over a browser-captured page snapshot and source-text
  pass, in place of the upstream Rust + WASM engine.
- Every rule description and fix hint is rewritten.
- `low-contrast` is raised to an error.
- `allowFonts`, `allowEasings` and the design tokens are configuration values, not files.
- A project waiver attribute, `data-detect-ignore`, works alongside the upstream one.
- `hover-layout-shift` inspects rendered stylesheet `:hover`/`:focus`/`:focus-visible` rules
  and state utilities against rest-state computed styles (and in source text) without
  requiring CDP pseudo-state forcing.
- Not ported: telemetry, the hosted design-direction service, the edit hook, live mode, and
  the browser extension.

### StyleGallery - viewport reflow

The reflow pass in `detect.ts` and the `viewport-reflow` rule follow StyleGallery's idea of
checking a layout across a width matrix: the page is rendered at 320, 375, 768, 1024 and
1440 px, an unbroken stress string is appended at 320 px, and any horizontal overflow is
reported. The idea comes from StyleGallery's `tests/pattern-runtime.spec.mjs` and its
layout-verification matrix; no StyleGallery code is copied.

- Source: https://github.com/changeroa/StyleGallery
- Pinned upstream commit: 6359054ded8f23bc5c0c12c512ec970e410dd36a
- Licences: code under MIT, documentation under CC BY 4.0.

```
MIT License

Copyright (c) 2026 IYEN

This license applies to the source code in this repository: scripts, CLI and
MCP server implementations, the website and server code under `site/`,
validators, and test code. The Markdown documentation, pattern and recipe
prose, and domain documents are licensed separately under CC BY 4.0; see
LICENSE-DOCS. Third-party material adapted into this repository keeps its
original rights; see NOTICE.

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
