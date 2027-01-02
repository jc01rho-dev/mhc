// SPDX-License-Identifier: MIT
//
// Bounded TLA-ts model of the client-admission receipt transitions fixed for this PR.
//
// Run: npx tla crates/maho-rpc/tla/admission_receipts.tla.ts
//
// Sources modeled:
//   crates/maho-rpc/src/client_admissions.rs  complete_queued / observe / transition_if
//
// Bounds and assumptions:
//   - One admission record starts queued. A clear request may scan it (pending_clear) before
//     claiming the receipt; a turn-start event may arrive at any interleaving.
//   - A transition claims the record under the ledger lock before appending its receipt, and a
//     scanned clear only clears a record still in the queued state.

type Phase = "queued" | "running" | "completed" | "cleared";
type Receipt = "none" | "queued" | "running" | "completed" | "cleared";

let phase: Phase = "queued";
let lastReceipt: Receipt = "queued";
let pendingClear = false;
let everRan = false;
let receiptCount = 1;

// A turn starts consuming the queued input.
export const start_turn = (): void => {
  if (phase !== "queued") return;
  phase = "running";
  lastReceipt = "running";
  everRan = true;
  receiptCount = receiptCount + 1;
};

// The queue is cleared while the record is still queued.
export const clear_now = (): void => {
  if (phase !== "queued") return;
  phase = "cleared";
  lastReceipt = "cleared";
  receiptCount = receiptCount + 1;
};

// clear_queued snapshots the queued record before claiming its receipt.
export const scan_for_clear = (): void => {
  if (pendingClear || phase !== "queued") return;
  pendingClear = true;
};

// The scanned clear reaches its claim: only a record still queued is cleared.
export const claim_scanned_clear = (): void => {
  if (!pendingClear) return;
  pendingClear = false;
  if (phase !== "queued") return;
  phase = "cleared";
  lastReceipt = "cleared";
  receiptCount = receiptCount + 1;
};

// The running turn ends.
export const finish_turn = (): void => {
  if (phase !== "running") return;
  phase = "completed";
  lastReceipt = "completed";
  receiptCount = receiptCount + 1;
};

// Invariants.
export const receipt_agrees_with_state = () => lastReceipt === phase;

export const a_started_input_is_never_cleared_by_a_scanned_clear = () =>
  !(everRan && phase === "cleared");

export const no_receipt_is_appended_for_a_losing_claim = () => receiptCount <= 3;

export const pending_clear_leaves_a_running_turn_untouched = () =>
  !(pendingClear && phase === "running" && lastReceipt !== "running");
