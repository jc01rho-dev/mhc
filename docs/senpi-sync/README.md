# senpi sync ledger methodology

How a senpi sync round builds and closes its ledger under `docs/senpi-sync/<range>/`.

This file exists because the `v2026.12.1-6` round collected only
`packages/coding-agent/CHANGELOG.md` (268 entries) and skipped the same window's other
package changelogs — `packages/ai` (20), `packages/agent` (2), `packages/senpi-codemode`
(14), `packages/tui` (1) = 37 entries. Among them was **senpi#7393** (upstream
`1178134c69`, merged as `a609748347`, already fixed on the fork in PR #704), which never
appeared in the ledger. See `v2026.12.1-6/omitted-packages-addendum.md`.

## Rule 1 — Every `packages/*/CHANGELOG.md`, not just coding-agent

A round's entry list is the union of **every** package changelog changed in the range, not
`packages/coding-agent/CHANGELOG.md` alone. Coding-agent releases reference features whose
changelog bullets live in `packages/ai`, `packages/agent`, `packages/senpi-codemode`,
`packages/tui`, `packages/server` and any other `packages/*` directory that has one.

## Rule 2 — Every first-parent merge whose diff touches `packages/*/src`

Every first-parent merge in the range whose diff touches `packages/*/src` is a candidate
code change and is checked against the fork. A changelog bullet is not the only evidence of
a change: a merge can land code with no bullet (or the bullet in a package other than
coding-agent).

## Rule 3 — Each item is checked against the fork, and carries a verdict

For every changelog entry and every first-parent src merge, the round writes one verdict
row: `ported` (with the mhc module), `port` (target module), `n/a` (with the reason),
`unmeasured` (with why), or a `GAP-ASSIGNED` / `FIXED-BY/#N` marker where applicable.
An item with no verdict is an open item, not a closed round.

## Measuring coverage (exact commands and counts)

Set `MIRROR` to the senpi bare mirror and `BASE`/`HEAD` to the range tags/commits.

```bash
MIRROR=/tmp/swarm-mirrors/senpi.git
BASE=<base-commit>     # e.g. 47333c26cd  (v2026.11.23)
HEAD=<head-commit>     # e.g. 95fd841bbe  (v2026.12.1-6)

# 1. Which package changelogs changed, and how many bullets each added.
GIT_PAGER=cat git --git-dir=$MIRROR diff --name-only $BASE $HEAD -- ':(glob)packages/*/CHANGELOG.md'
GIT_PAGER=cat git --git-dir=$MIRROR diff -U0 $BASE $HEAD -- ':(glob)packages/*/CHANGELOG.md' | grep -c '^+- '
# per-package bullet counts:
for f in $(GIT_PAGER=cat git --git-dir=$MIRROR diff --name-only $BASE $HEAD -- ':(glob)packages/*/CHANGELOG.md'); do
  printf '%-40s %s\n' "$f" "$(GIT_PAGER=cat git --git-dir=$MIRROR diff -U0 $BASE $HEAD -- "$f" | grep -c '^+- ')"
done

# 2. Every first-parent merge whose diff touches packages/*/src.
GIT_PAGER=cat git --git-dir=$MIRROR log --first-parent --merges --oneline $BASE..$HEAD -- ':(glob)packages/*/src/**' | wc -l
GIT_PAGER=cat git --git-dir=$MIRROR log --first-parent --merges --oneline $BASE..$HEAD -- ':(glob)packages/*/src/**'

# 3. Whole-range totals for the ledger header.
GIT_PAGER=cat git --git-dir=$MIRROR log --first-parent --oneline $BASE..$HEAD | wc -l         # first-parent commits
GIT_PAGER=cat git --git-dir=$MIRROR log --first-parent --merges --oneline $BASE..$HEAD | wc -l # first-parent merges
GIT_PAGER=cat git --git-dir=$MIRROR log --oneline --no-merges $BASE..$HEAD | wc -l             # non-merge commits
```

Notes that bit the v2026.12.1-6 round:

- A bare `-- 'packages/*/src'` pathspec matches nothing at the directory level; use
  `':(glob)packages/*/src/**'` (or `packages/coding-agent/src` per package) to walk files.
- `git diff --name-only ... -- 'packages/*/CHANGELOG.md'` without `:(glob)` works because
  git expands a `*` path component across directories, but `:(glob)` makes the intent
  explicit and matches the `src/**` form.
- A package whose changelog only gained release headings (`packages/server` in
  v2026.12.1-6: 176 added lines, 0 bullets) still counts as measured and reports 0.

### Worked example: v2026.11.23..v2026.12.1-6

| package changelog | bullets added |
|---|---:|
| `packages/coding-agent` | 268 |
| `packages/ai` | 20 |
| `packages/senpi-codemode` | 14 |
| `packages/agent` | 2 |
| `packages/tui` | 1 |
| `packages/server` | 0 (headings only) |
| **total** | **305** |

- `git diff --name-only` listed 6 `packages/*/CHANGELOG.md` files; `grep -c '^+- '` over
  all of them = 305 (268 coding-agent + 37 omitted).
- First-parent merges touching `packages/*/src/**`: 227 (of 309 first-parent merges,
  353 first-parent commits, 1433 non-merge commits).

## Pre-close checklist

A round may not close (no `PINS.md` / `SENPI_CATALOG_PIN` bump, no "done") until all of
these hold:

1. **Every package changelog in range is in the ledger.** Every file returned by
   `diff --name-only $BASE $HEAD -- ':(glob)packages/*/CHANGELOG.md'` either has its
   entries enumerated in the round ledger (or an addendum), or is recorded as 0-bullet
   (headings only). The count of enumerated bullets equals `grep -c '^+- '` across all
   packages.
2. **Every first-parent src merge is checked.** Every line from
   `log --first-parent --merges $BASE..$HEAD -- ':(glob)packages/*/src/**'` has a verdict
   (ported / port / n/a), or is shown to be a release/merge commit carrying no source
   delta of its own.
3. **Each entry carries a verdict.** No row is left without `ported`, `port`, `n/a`,
   `unmeasured`, `GAP-ASSIGNED` or `FIXED-BY/#N`.
4. **Coverage counts are recorded** in the ledger header (per-package bullet counts,
   first-parent src-merge count, tag range) and they agree with a re-run of the commands
   above.
5. **Omitted-package addendum exists** if any package changelog outside coding-agent had
   entries; it lists the exact bullets with verdicts and cites this methodology.
