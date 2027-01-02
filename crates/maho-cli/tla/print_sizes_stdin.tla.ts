// SPDX-License-Identifier: MIT
//
// Bounded TLA-ts model of the CLI startup ordering fixed for this PR.
//
// Run: npx tla crates/maho-cli/tla/print_sizes_stdin.tla.ts
//
// Sources modeled:
//   crates/maho-cli/src/cli/runtime.rs  early_stdin / print_prompt_sizes branch
//   packages/coding-agent/src/main.ts   1621-1622 printPromptSizes before readPipedStdin
//
// Bounds and assumptions:
//   - One process start with an open stdin pipe (stdin never reaches EOF while the model runs).
//   - `--print-prompt-sizes` selects the report-and-exit path; any other print/json run selects
//     print mode and waits on stdin before its turn.

type Mode = "undecided" | "print" | "print_sizes";
type Phase = "start" | "stdin_wait" | "report_ready" | "done";

let mode: Mode = "undecided";
let phase: Phase = "start";
let stdinOpen = true;
let waitedStdin = false;

// A normal print/json process starts and reads piped stdin before creating the session.
export const start_print_mode = (): void => {
  if (mode !== "undecided") return;
  mode = "print";
  phase = "stdin_wait";
  waitedStdin = true;
};

// --print-prompt-sizes skips stdin and goes straight to the report.
export const start_print_prompt_sizes = (): void => {
  if (mode !== "undecided") return;
  mode = "print_sizes";
  phase = "report_ready";
};

// The stdin reader finishes only when the harness closes the pipe.
export const close_stdin = (): void => {
  stdinOpen = false;
  if (phase === "stdin_wait") phase = "done";
};

// The sizes report prints and the process exits.
export const finish_report = (): void => {
  if (mode !== "print_sizes" || phase !== "report_ready") return;
  phase = "done";
};

// Invariants.
export const print_sizes_never_enters_the_stdin_wait = () =>
  mode !== "print_sizes" || (!waitedStdin && phase !== "stdin_wait");

export const print_mode_waits_for_stdin_before_its_turn = () =>
  mode !== "print" || phase === "start" || waitedStdin;
