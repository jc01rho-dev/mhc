# Todo senpi-engine-automount: maho-machine-ops automount trigger detection and isolated realpath (senpi v2026.11.23, senpi#7158 / #7157)

Ports senpi PR `#7158` (`44cb2dc5b`, fixes `#7157`: commits `012c41356`, `46873332d`, `fcb053c78`, `473d1cb85`, `1a848cf20`) into `crates/maho-machine-ops`.

| TS path | Rust path | TS tests | Rust tests | status |
|---|---|---:|---:|---|
| files/mount-table.ts | src/files/mount_table.rs | 0 | 0 | done |
| files/automount-realpath.ts | src/files/automount_realpath.rs | 0 | 0 | done |
| files/automount-trigger.ts | src/files/automount_trigger.rs | 0 | 0 | done |
| files/mutation-queue.ts | src/files/path_lock.rs | 0 | 0 | partial: per-canonical-path slot and automount trigger text key |
| policy/filesystem.ts | src/policy/filesystem.rs | 0 | 0 | done |
| rpc/machine-op/real-path.ts | src/real_path.rs | 0 | 0 | done |
| test/automount-trigger.test.ts | tests/automount_trigger.rs | 13 | 13 | done |

## Later upstream changes

- senpi#8710 (`perf(coding-agent): reuse path walks and automount answers within one permission decision`):
  the automount part is ported — `unmounted_automount_path` returns early when no autofs entry of the
  view contains the alias-mapped path (`under_autofs_root`), instead of scanning every mount for the
  path's deepest owner. The answer is unchanged: a `Some` answer already required every deepest owner
  to be an autofs entry, so an autofs entry containing the path was a necessary condition.
  The stale-view gating the PR adds to the synchronous probe is already how `AutomountTriggerLookup::lookup`
  works (it re-reads only once the cached view is older than `MOUNT_VIEW_MAX_AGE`), and the fork has no
  synchronous trigger probe at all. The permission half of the PR (one decision reusing its path walks,
  automount answers and bundled resource roots across fact rounds) is NOT-APPLICABLE: it is built on
  senpi#4565's `PathFacts`/`decideWithPathFacts` rounds and `realpathWithoutOpen`'s `remember` hook, none of
  which this port has — `crates/builtins/maho-ext-permission-system` decides each request in one pass.
