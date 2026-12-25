# omo v5.1.188 computer use: admission, routes, lease (issue #579)

Source: oh-my-openagent `crates/omo-computer-*`, applied as per-commit 3-way merges onto the fork crates.
Not compiled or tested locally; CI compiles it.

| omo commit | verdict |
|---|---|
| `42a51882d6` eval admission with replay-before-commit | ported (`consent/admission`); the TLA model and its CI script are n/a (no `specs/tla` here) |
| `6a342802a0` capture route contracts | ported, with its follow-ups `190b31cead`, `c7c32e9bd4` |
| `d3f318963a` route selection before delivery | ported |
| `0ad6b32a55` route selection after initial refusal checks | ported |
| `2ff36e84f3` stop input until the cell observes | ported, with `9f68850402` |
| `d8e61167b4` stopped cell recoverable | ported, with `8910691637` |
| `1e536066d7` restore foreground lease origins | ported |
| `96e96bcc68` re-acquire expired leases | ported; the TLA model is n/a |
| `715af1d0fd` release leases while stdout is blocked | ported |
| `ac7b25e225` expire idle leases while waiting for input | ported, with the `idle_lease.rs` part of `afc8fd9b87` |

Prerequisite: the mutate funnel is split by stage (`admit.rs`, `send.rs`, `finish.rs`) as in omo `62f58a7e1a`.

Not ported here: `eae484ea93` (bounded delayed observation settles, not listed in #579); the
`senpi-desktop-engine` half of `afc8fd9b87`; macOS Space placement, grant diagnosis and Windows
virtual-desktop placement (#580). The generated TypeScript protocol package does not exist in this fork.
