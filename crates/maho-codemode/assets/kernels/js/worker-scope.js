import { randomUUID } from "node:crypto";
import { rmSync } from "node:fs";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { assertCellLive, onCellRelease, runOutsideCell } from "./cell-run-context.js";
import { terminateProcessGroups, terminateProcessTrees } from "./process-tree.js";

export const scopedChild = Symbol("senpi.scope.child");

// Mirrors SCOPE_MONITOR_OP in src/bridge/reserved.rs.
const SCOPE_MONITOR_OP = "scope-monitor";
const CHILD_STOP_GRACE_MS = 2_000;
const ENDED_WATCH_RE = /^No terminal session found with id/u;

/**
 * Installs `scope()`: an AsyncDisposableStack whose helpers start a resource and register its teardown, so
 * `await using s = scope()` closes everything the block opened when it exits, on success or throw. Disposal is the
 * native stack's: once only, in reverse order, every teardown attempted. `move()` hands the open resources on.
 * Teardown runs outside the cell context, so it still works after the cell was stopped; a stopped cell's children are
 * also ended by the runtime, its servers and temp dirs by the release hooks below, its watches by the host.
 */
export function installScopeHelper({ callTool, emitStatus, moveChild, releaseGroup, scopeRoot = tmpdir() }) {
	class CellScope extends AsyncDisposableStack {
		#children = [];
		#watches = [];

		#assertOpen() {
			assertCellLive();
			if (this.disposed) throw new ReferenceError("Scope is already disposed");
		}

		move() {
			const stack = super.move();
			for (const child of this.#children) moveChild(child);
			for (const watch of this.#watches) emitStatus({ op: SCOPE_MONITOR_OP, moved: true, ...watch });
			return stack;
		}

		serve(options) {
			this.#assertOpen();
			const server = Bun.serve(options);
			const stop = () => runOutsideCell(() => server.stop(true));
			try {
				super.defer(() => {
					forget();
					return stop();
				});
				const forget = onCellRelease(stop);
			} catch (error) {
				stop();
				throw error;
			}
			return server;
		}

		spawn(command, options) {
			this.#assertOpen();
			// Bun only creates a separate POSIX group with detached:true. Share its one-shot
			// closer with the runtime until a successful move hands it to the stack alone.
			const scopeId = process.platform === "win32" ? undefined : randomUUID();
			let stopping;
			let released = false;
			const releaseIfEmpty = () => {
				if (released || process.platform === "win32") return;
				try {
					process.kill(-child.pid, 0);
				} catch (error) {
					// Only ESRCH proves the group is gone. Never revisit a freed PGID on later disposal.
					if (error?.code !== "ESRCH") return;
					released = true;
					releaseGroup(child.pid, scopeId);
				}
			};
			const stop = () => stopping ??= runOutsideCell(async () => {
				if (!released) await stopChild(child);
				releaseIfEmpty();
			});
			const owned = { ...(Array.isArray(command) ? options : command), [scopedChild]: { stop, scopeId } };
			if (scopeId) {
				owned.detached = true;
				// Descendants inherit the worker's host-assigned scope and this spawn's identity.
				owned.env = { ...(owned.env ?? process.env), __SENPI_SCOPE_GROUP: `${basename(scopeRoot)}:${scopeId}` };
			}
			const child = Array.isArray(command) ? Bun.spawn(command, owned) : Bun.spawn(owned);
			child.exited.then(releaseIfEmpty, releaseIfEmpty);
			try {
				super.defer(stop);
				this.#children.push(child);
			} catch (error) {
				void stop();
				throw error;
			}
			return child;
		}

		async tempDir(prefix = "eval-scope-") {
			this.#assertOpen();
			if (!prefix || prefix === "." || prefix === ".." || /[/\\]/u.test(prefix)) throw new TypeError("Expected a directory name prefix");
			const path = await mkdtemp(join(scopeRoot, prefix));
			const remove = () => runOutsideCell(() => rm(path, { recursive: true, force: true }));
			try {
				this.#assertOpen();
				super.defer(() => {
					forget();
					return remove();
				});
				const forget = onCellRelease(() => runOutsideCell(() => rmSync(path, { recursive: true, force: true })));
			} catch (error) {
				await remove();
				throw error;
			}
			return path;
		}

		async monitor(args) {
			this.#assertOpen();
			if (args?.persistent === true) {
				throw new TypeError("scope().monitor() ends its watch with the scope; start a standing watch with tool.monitor({ persistent: true })");
			}
			const result = await callTool("monitor", args ?? {});
			const bashId = result?.details?.bash_id;
			if (isToolError(result) || typeof bashId !== "string") throw new Error(`monitor did not start a watch: ${result?.text ?? String(result)}`);
			const scopeToken = result.scopeToken;
			delete result.scopeToken;
			emitStatus({ op: SCOPE_MONITOR_OP, bashId, held: true });
			const stop = async () => {
				const stopped = await callTool("kill_bash", { bash_id: bashId, ...(scopeToken && { scopeToken }) });
				if (isToolError(stopped) && !ENDED_WATCH_RE.test(stopped.text ?? "")) throw new Error(`kill_bash ${bashId}: ${stopped.text}`);
				emitStatus({ op: SCOPE_MONITOR_OP, bashId, held: false });
			};
			try {
				super.defer(stop);
				this.#watches.push({ bashId, scopeToken });
			} catch (error) {
				await stop();
				throw error;
			}
			return result;
		}
	}
	globalThis.scope = () => new CellScope();
}

async function stopChild(child) {
	const leaderExited = child.exitCode !== null || child.signalCode !== null;
	const options = { graceMs: CHILD_STOP_GRACE_MS, settled: child.exited };
	await Promise.all([
		terminateProcessGroups([{ pgid: child.pid, leaderExited }], options),
		leaderExited ? undefined : terminateProcessTrees([child.pid], options),
		child.exited,
	]);
}

function isToolError(result) {
	return result !== null && typeof result === "object" && (result.hasError === true || result.isError === true);
}
