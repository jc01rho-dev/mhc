// SPDX-License-Identifier: MIT
//
// Bounded TLA-ts model of the client-admission receipt transitions fixed for this PR.
//
// Run: npx tla crates/maho-rpc/tla/admission_receipts.tla.ts
//
// Sources modeled:
//   crates/maho-rpc/src/client_admissions.rs  complete_queued / observe / edit_queued_text /
//                                             transition_if / save
//
// Bounds and assumptions:
//   - One admission record starts queued. A clear request may scan it (pendingClear) before
//     claiming the receipt; a queued edit or a turn-start event may arrive at any interleaving.
//   - A transition mutex is held across claim, receipt append and status publication, so only
//     one transition can be in flight; the model separates claim (phase change, pendingReceipt)
//     from the append that publishes it (finish_append).
//   - A scanned clear only claims a record still queued and not claimed by another transition;
//     a losing claim appends nothing and counts no receipt.

type Phase = "queued" | "running" | "completed" | "cleared";
type Receipt = "none" | "queued" | "queued_edited" | "running" | "completed" | "cleared";

let phase: Phase = "queued";
let lastReceipt: Receipt = "queued";
let pendingReceipt: Receipt = "none";
let transitionBusy = false;
let pendingClear = false;
let claims = 0;
let receiptCount = 1;
let everRan = false;
let edited = false;

// edit_queued_text claims the edited queued record before appending its receipt.
export const begin_edit = (): void => {
  if (edited || transitionBusy || phase !== "queued") return;
  edited = true;
  transitionBusy = true;
  pendingReceipt = "queued_edited";
  claims = claims + 1;
};

// A turn starts consuming the queued input.
export const begin_start = (): void => {
  if (transitionBusy || phase !== "queued") return;
  transitionBusy = true;
  phase = "running";
  everRan = true;
  pendingReceipt = "running";
  claims = claims + 1;
};

// The queue is cleared while the record is still queued.
export const begin_clear = (): void => {
  if (transitionBusy || phase !== "queued") return;
  transitionBusy = true;
  phase = "cleared";
  pendingReceipt = "cleared";
  claims = claims + 1;
};

// clear_queued snapshots a queued record before claiming its receipt.
export const scan_for_clear = (): void => {
  if (pendingClear) return;
  pendingClear = true;
};

// The scanned clear reaches its claim: only a queued record with no transition in flight claims it.
export const claim_scanned_clear = (): void => {
  if (!pendingClear) return;
  pendingClear = false;
  if (transitionBusy || phase !== "queued") return;
  transitionBusy = true;
  phase = "cleared";
  pendingReceipt = "cleared";
  claims = claims + 1;
};

// The running turn ends.
export const begin_finish_turn = (): void => {
  if (transitionBusy || phase !== "running") return;
  transitionBusy = true;
  phase = "completed";
  pendingReceipt = "completed";
  claims = claims + 1;
};

// The in-flight transition appends its receipt and publishes status, then releases the mutex.
export const finish_append = (): void => {
  if (!transitionBusy || pendingReceipt === "none") return;
  lastReceipt = pendingReceipt;
  pendingReceipt = "none";
  receiptCount = receiptCount + 1;
  transitionBusy = false;
};

// Invariants.
export const receipt_agrees_with_state_when_settled = () =>
  transitionBusy ||
  (phase === "queued" && (lastReceipt === "queued" || lastReceipt === "queued_edited")) ||
  (phase !== "queued" && lastReceipt === phase);

export const receipt_count_matches_successful_claims = () =>
  (transitionBusy && receiptCount === claims) ||
  (!transitionBusy && receiptCount === 1 + claims);

export const a_started_input_is_never_cleared_by_a_scanned_clear = () =>
  !(everRan && phase === "cleared");

export const a_pending_append_belongs_to_the_claimed_state = () =>
  !transitionBusy ||
  (pendingReceipt === "queued_edited" && phase === "queued") ||
  (pendingReceipt === "running" && phase === "running") ||
  (pendingReceipt === "completed" && phase === "completed") ||
  (pendingReceipt === "cleared" && phase === "cleared");
