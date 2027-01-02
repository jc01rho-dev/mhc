// SPDX-License-Identifier: MIT
//
// Bounded TLA-ts model of the idle-eviction decision/command interleaving fixed for this PR.
//
// Run: npx tla crates/maho-rpc/tla/idle_eviction.tla.ts
//
// Sources modeled:
//   crates/maho-rpc/src/multi_session_host.rs   run_idle_policy / evict_idle_session
//   crates/maho-rpc/src/worker_session_registry.rs force_close_if_idle
//
// Bounds and assumptions:
//   - One open session; an idle sweep snapshots last_command_at (modeled as epoch 0..2) and
//     spawns an eviction task that runs later.
//   - A routed command bumps epoch immediately; a turn may start/finish independently.
//   - The eviction task closes the session only if it is still open, the command epoch still
//     equals the sweep decision, and the session is not busy. Otherwise it drops the decision.

type Epoch = 0 | 1 | 2;

let open = true;
let closed = false;
let busy = false;
let evicting = false;
let epoch: Epoch = 0;
let decisionEpoch: Epoch = 0;

// A command is routed to the session; its last_command_at moves past the sweep snapshot.
export const route_command = (): void => {
  if (!open || closed || epoch === 2) return;
  epoch = epoch === 0 ? 1 : 2;
};

// The routed prompt starts executing.
export const start_turn = (): void => {
  if (!open || closed || busy) return;
  busy = true;
};

// The turn finishes.
export const finish_turn = (): void => {
  if (!busy) return;
  busy = false;
};

// run_idle_policy snapshots the session's last_command_at and spawns an eviction task.
export const sweep_decide_evict = (): void => {
  if (!open || closed || busy || evicting) return;
  evicting = true;
  decisionEpoch = epoch;
};

// The spawned eviction task runs and revalidates its stale decision.
export const evict_worker = (): void => {
  if (!evicting) return;
  evicting = false;
  if (!open || closed || busy || epoch !== decisionEpoch) return;
  open = false;
  closed = true;
};

// Invariants.
export const never_closes_a_busy_session = () => !(closed && busy);

export const closes_only_while_the_command_epoch_still_matches_the_decision = () =>
  !closed || epoch === decisionEpoch;

export const an_eviction_never_leaves_and_closes_a_busy_session = () =>
  !(evicting && busy && closed);

export const a_stale_or_busy_decision_leaves_the_session_open = () =>
  evicting || closed || open;
