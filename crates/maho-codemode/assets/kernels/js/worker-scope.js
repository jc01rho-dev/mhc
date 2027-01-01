import { randomUUID } from "node:crypto";
import { closeSync, constants, openSync, rmSync, writeSync } from "node:fs";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { assertCellLive, onCellRelease, runOutsideCell } from "./cell-run-context.js";
import { terminateProcessTrees } from "./process-tree.js";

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
export function installScopeHelper({ callTool, emitStatus, moveChild, releaseGroup, scopeRoot = tmpdir(), report }) {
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
			const owned = Array.isArray(command) ? { ...options, cmd: command } : { ...command };
			const scopeId = process.platform === "win32" ? undefined : randomUUID();
			let stopping;
			const stop = () => stopping ??= runOutsideCell(async () => {
				if (lease) {
					await lease.stop(child);
					releaseGroup(child.pid, scopeId);
				} else {
					await stopChild(child, report);
				}
			});
			owned[scopedChild] = { stop, scopeId };
			const lease = scopeId && groupLease(owned, scopeRoot, scopeId);
			let child;
			try {
				child = Bun.spawn(owned);
			} catch (error) {
				lease?.close();
				throw error;
			}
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

// The detached shell execs the payload in place: Bun still owns the real PID, pipes and exit
// status. Its background reader stays in that session even after every payload process exits.
// Open fd 9 before forking so the reader cannot block opening the FIFO if the worker dies
// during startup. Only the worker keeps a writer; EOF is also a forced retirement request.
const LAUNCH = `
{
	/bin/sh -c '
		trap "" HUP TERM
		while IFS= read -r request; do
			case "$request" in
				"TERM:$1:$__SENPI_SCOPE_GROUP") kill -TERM 0 ;;
				"KILL:$1:$__SENPI_SCOPE_GROUP") break ;;
			esac
		done
		kill -KILL 0
	' scope-anchor "$$" <"$1" >/dev/null 2>&1 3>&- 4>&- 5>&- 6>&- 7>&- 8>&- 9>&- &
} 9<>"$1" || exit 1
shift
exec "$@"`;

function groupLease(owned, root, id) {
	const [file, ...args] = owned.cmd;
	const executable = Bun.which(file, { cwd: owned.cwd, PATH: owned.env?.PATH });
	if (!executable) throw Object.assign(new Error(`Executable not found in $PATH: "${file}"`), { code: "ENOENT" });
	const path = join(root, id);
	const marker = `${basename(root)}:${id}`;
	owned.env = { ...(owned.env ?? process.env), __SENPI_SCOPE_GROUP: marker };
	owned.detached = true;
	owned.cmd = ["/bin/sh", "-c", LAUNCH, "sh", path, executable, ...args];
	const fifo = Bun.spawnSync(["/usr/bin/mkfifo", "-m", "600", path]);
	if (!fifo.success) throw new Error(`Cannot create scope FIFO: ${fifo.stderr.toString()}`);
	let fd;
	try {
		fd = openSync(path, constants.O_RDWR | constants.O_NONBLOCK);
	} catch (error) {
		rmSync(path, { force: true });
		throw error;
	}
	const close = () => {
		closeSync(fd);
		rmSync(path, { force: true });
	};
	return {
		close,
		async stop(child) {
			try {
				writeSync(fd, `TERM:${child.pid}:${marker}\n`);
				await waitForGroup(child.pid, 1);
				writeSync(fd, `KILL:${child.pid}:${marker}\n`);
				await waitForGroup(child.pid, 0);
				await child.exited;
			} finally {
				close();
			}
		},
	};
}

// A snapshot only shortens the grace period. Never address a signal by a remembered PGID.
async function waitForGroup(group, remaining) {
	const deadline = Date.now() + CHILD_STOP_GRACE_MS;
	do {
		const ps = Bun.spawn(["/bin/ps", "-axo", "pgid=,stat="], {
			stdout: "pipe", stderr: "ignore", timeout: CHILD_STOP_GRACE_MS,
		});
		const rows = (await ps.stdout.text()).split("\n");
		if (await ps.exited !== 0) return;
		const live = rows.filter(row => {
			const [pgid, state] = row.trim().split(/\s+/u);
			return Number(pgid) === group && state && !state.startsWith("Z");
		});
		if (live.length <= remaining) return;
		await Bun.sleep(25);
	} while (Date.now() < deadline);
}

async function stopChild(child, report) {
	if (child.exitCode === null && child.signalCode === null) {
		await terminateProcessTrees([child.pid], { graceMs: CHILD_STOP_GRACE_MS, settled: child.exited, report });
	}
	await child.exited;
}

function isToolError(result) {
	return result !== null && typeof result === "object" && (result.hasError === true || result.isError === true);
}
