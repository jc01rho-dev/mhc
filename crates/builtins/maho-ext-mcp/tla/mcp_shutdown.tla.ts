// SPDX-License-Identifier: MIT
//
// Bounded TLA-ts model of the MCP transport start/shutdown protocol touched by #986.
//
// Run: npx tla crates/builtins/maho-ext-mcp/tla/mcp_shutdown.tla.ts
//
// Sources modeled:
//   crates/builtins/maho-ext-mcp/src/transport.rs  materialize / connect_mcp_transport /
//                                                   shutdown_mcp_transport
//   crates/builtins/maho-ext-mcp/src/service.rs     sync_from_config startup race / dispose
//
// Bounds and assumptions:
//   - One transport, one connect attempt, one shutdown request; the remote server is adversarial
//     and may answer discovery/initialize before shutdown, after shutdown, or never.
//   - A shutdown request cancels the in-flight connect immediately (transport abort signal), so a
//     late server answer cannot publish a client.
//   - The deferred continuation settles after cancellation; catalog registration is only reachable
//     from a live (non-shutdown) connected transport.

type Phase = "idle" | "starting" | "connected" | "cancelling" | "closed";

let phase: Phase = "idle";
let shutdownRequested = false;
let connectSettled = false;
let catalogRegistered = false;

// A startup-race connect begins (materialize starts discovery).
export const begin_connect = (): void => {
  if (phase !== "idle" || shutdownRequested) return;
  phase = "starting";
  connectSettled = false;
};

// Discovery and initialize complete before any shutdown request: the client is published.
export const complete_connect = (): void => {
  if (phase !== "starting" || shutdownRequested) return;
  phase = "connected";
  connectSettled = true;
};

// shutdown_mcp_transport aborts whatever is in flight and closes a live transport immediately;
// it never waits for the server answer.
export const request_shutdown = (): void => {
  if (shutdownRequested) return;
  shutdownRequested = true;
  if (phase === "starting") {
    phase = "cancelling";
  } else if (phase === "connected") {
    phase = "closed";
  }
};

// The aborted connect future returns, so its deferred continuation settles promptly.
export const settle_cancelled_connect = (): void => {
  if (phase !== "cancelling") return;
  phase = "closed";
  connectSettled = true;
};

// With no connect ever started, shutdown still settles the (empty) deferred set.
export const settle_idle = (): void => {
  if (phase !== "idle" || !shutdownRequested || connectSettled) return;
  connectSettled = true;
};

// The deferred continuation registers its catalog/tools; only a live connected transport that
// was never asked to shut down can do this.
export const register_catalog = (): void => {
  if (phase !== "connected" || shutdownRequested || !connectSettled) return;
  catalogRegistered = true;
};

// Invariants.
export const no_client_published_after_shutdown = () =>
  !(shutdownRequested && phase === "connected");

export const shutdown_never_leaves_a_starting_transport = () =>
  !shutdownRequested || phase !== "starting";

export const cancellation_comes_only_from_shutdown = () =>
  phase !== "cancelling" || shutdownRequested;

export const catalog_registration_requires_settled_connect = () =>
  !catalogRegistered || connectSettled;
