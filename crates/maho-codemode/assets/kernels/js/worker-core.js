import { assertCellLive, currentCell, releaseCell, releasedCellError, runInCell } from "./cell-run-context.js";
import { kernelToolCallContext } from "./kernel-tools-context.js";
import { kernelToolError } from "./kernel-tools-errors.js";
import { createKernelToolPump } from "./kernel-tools-pump.js";
import { hostDeniedError, hostToolRefusal } from "./kernel-tools-scope.js";
import { JsWorkerRuntime } from "./worker-runtime.js";
import { formatValueRepr } from "./value-repr.js";
import { createHeapProbe } from "./worker-heap.js";
import { readProcessFootprint } from "./process-footprint.js";
import { installKernelWebView } from "./worker-webview.js";
import { installSecretResolverHook } from "./worker-secret-fill.js";
import { createRetireOffer } from "./retire-offer.js";
import { captureGlobalBaseline, REPORTED_GLOBAL_NAMES, userGlobalNames } from "./worker-global-sizes.js";

// Mirrors INTERRUPT_ACK_OP and CHILD_LIFECYCLE_OP in src/bridge/reserved.ts (this worker file cannot import TypeScript).
const INTERRUPT_ACK_OP = "interrupt-ack";
const CHILD_LIFECYCLE_OP = "child";

// Mirrors SESSION_ENVIRONMENT_KEYS in src/kernels/session-env.ts (this worker file
// cannot import TypeScript). Keys the active session does not set must be dropped so a
// value inherited from the host environment never leaks into a cell or its children.
const SESSION_ENVIRONMENT_KEYS = [
	"PI_SESSION_ID",
	"PI_SESSION_FILE",
	"PI_SESSION_CWD",
	"PI_GOAL_STORE_FILE",
	"PI_PROVIDER",
	"PI_MODEL",
	"PI_REASONING_LEVEL",
	"OMO_BROWSER_ENGINE",
	"SENPI_KERNEL_BASH",
];

export function createWorkerCore(transport, options) {
	let runtime = null;
	let globalBaseline = null;
	let heapProbe = null;
	let activeCell = null;
	// `jsCells.scope`: stopping a cell releases what its scope() opened.
	let releasesCells = false;
	const pendingTools = new Map();
	const nestedInvokes = new Map();
	const pendingWebViewPorts = new Map();
	const kernelTools = createKernelToolPump({
		getRuntime: () => runtime,
		emit: (message) => transport.send(message),
		nestedInvokes,
	});

	function emit(message) {
		if (options.processModeMemory && message.type === "result") {
			const liveBytes = readProcessFootprint();
			delete message.memory;
			if (liveBytes !== undefined) message.memory = { liveBytes, measure: "footprint" };
		}
		transport.send(message);
	}

	async function runCell(message) {
		if (!runtime) {
			emit({ type: "result", cellId: message.cellId, ok: false, error: { message: "JS runtime not initialized" }, durationMs: 0 });
			return;
		}
		const startedAtMs = performance.now();
		const cell = { cellId: message.cellId, bridgeCellToken: message.bridgeCellToken, interruption: null };
		const finish = result => {
			emit({ type: "result", cellId: message.cellId, ...result, durationMs: durationMs(startedAtMs), ...runtime.memoryReport, ...globalsReport() });
		};
		activeCell = cell;
		retire.end();
		try {
			if (message.modelEnv) applyModelEnvironment(message.modelEnv);
			const run = () => runtime.run(message.code, message.cellId, {
				emit: (event) => {
					if (!releasedCellError()) emit(event);
				},
				callTool,
			});
			const outcome = await runInCell(cell, run);
			finish({ ok: true, valueRepr: formatValueRepr(outcome.value, { autoDisplay: outcome.autoDisplay }) });
		} catch (error) {
			finish({ ok: false, error: bridgeError(error) });
		} finally {
			activeCell = null;
		}
	}

	// senpi#8106: the user globals defined after the cell, so the host can name what a lost kernel took with it.
	function globalsReport() {
		if (globalBaseline === null) return {};
		const names = userGlobalNames(globalBaseline, runtime?.preludeExports);
		return { globalCount: names.length, globalNames: names.slice(0, REPORTED_GLOBAL_NAMES) };
	}

	async function callTool(toolName, args, scoped = false) {
		assertCellLive();
		const nested = kernelToolCallContext.getStore();
		if (!nested && activeCell?.interruption) throw activeCell.interruption;
		if (nested?.signal.aborted) throw nested.signal.reason;
		// A scoped kernel-tool call is refused here, before anything reaches the host bridge, so the
		// closure sees a rejected promise and the parent's own cells keep their full tool surface (#1731).
		if (nested) {
			const refusal = hostToolRefusal(nested.scope, toolName);
			if (refusal) throw hostDeniedError(toolName, nested.callId, refusal);
		}
		const bag = nested?.pendingTools ?? pendingTools;
		const callId = `js-${crypto.randomUUID()}`;
		const promise = new Promise((resolve, reject) => bag.set(callId, { resolve, reject }));
		// A tool call waits on the host: the worker must stay alive even if a retire offer is open.
		retire.end();
		const cellToken = toolName === "__eval_binding__" ? currentCell()?.bridgeCellToken : undefined;
		emit({ type: "tool-call", callId, toolName, args, ...(scoped ? { scoped: true } : {}), ...(cellToken === undefined ? {} : { cellToken }) });
		return await promise;
	}

	function requestWebViewPort() {
		const requestId = crypto.randomUUID();
		const promise = new Promise((resolve, reject) => pendingWebViewPorts.set(requestId, { resolve, reject }));
		retire.end();
		emit({ type: "webview-connect", requestId });
		return promise;
	}

	function interruptCell(reason) {
		if (!activeCell || activeCell.interruption || !runtime) return;
		const interruption = cellInterruptedError(reason);
		activeCell.interruption = interruption;
		for (const [callId, pending] of pendingTools) {
			pendingTools.delete(callId);
			pending.reject(interruption);
		}
		kernelTools.abortAll(kernelToolError("kernel_tool_stale", interruption.message));
		emit({ type: "status", event: { op: INTERRUPT_ACK_OP, cellId: activeCell.cellId, shellWaitActive: runtime.shellWaitActive } });
		runtime.interrupt();
		if (releasesCells) {
			for (const error of releaseCell(activeCell)) emit({ type: "text", stream: "stderr", data: `[eval] a resource the stopped cell opened would not close: ${String(error)}\n` });
		}
	}

	// A tool a cell defined stays callable between cells, so its kernel is never retired.
	const retire = createRetireOffer({
		transport,
		emit,
		occupied: () =>
			activeCell !== null ||
			pendingTools.size > 0 ||
			pendingWebViewPorts.size > 0 ||
			nestedInvokes.size > 0 ||
			(runtime?.kernelTools.defined().length ?? 0) > 0,
	});

	function onMessage(message) {
		// The host holds every message back while an offer is open; one arriving anyway ends the offer first.
		retire.end();
		if (message.type === "retire-offer") {
			retire.offer();
			return;
		}
		// The host gave up waiting for an answer: the offer is already over on its side.
		if (message.type === "retire-cancel") return;
		if (kernelTools.handle(message)) return;
		if (message.type === "kernel-tools-names") {
			runtime?.kernelTools.setCollisionNames(message.hostToolNames ?? [], message.foreignLanguageNames ?? []);
			return;
		}
		if (message.type === "webview-port") {
			const pending = pendingWebViewPorts.get(message.requestId);
			pendingWebViewPorts.delete(message.requestId);
			if (message.ok) pending?.resolve(message.port);
			else pending?.reject(errorFromBridge(message.error));
			return;
		}
		if (message.type === "init") {
			applySessionEnvironment(message.sessionEnv);
			installKernelWebView(requestWebViewPort);
			installSecretResolverHook(callTool);
			releasesCells = message.scopeHelper === true;
			runtime = new JsWorkerRuntime({
				cwd: options.cwd,
				parallelPoolWidth: options.parallelPoolWidth,
				localRoots: message.connection.localRoots,
				artifactsDir: message.connection.artifactsDir,
				kernelGeneration: message.kernelGeneration ?? 1,
				hostToolNames: message.hostToolNames ?? [],
				foreignLanguageNames: message.foreignLanguageNames ?? [],
				scopeHelper: releasesCells,
				scopeRoot: message.scopeRoot,
				onKernelToolDefined: () => retire.end(),
				onChildEvent: (event) => emit({ type: "status", event: { op: CHILD_LIFECYCLE_OP, ...event } }),
				onShellWaitChange: () => {
					if (activeCell?.interruption) emit({ type: "status", event: { op: INTERRUPT_ACK_OP, cellId: activeCell.cellId, shellWaitActive: runtime.shellWaitActive } });
				},
				memory: options.processModeMemory ? undefined : message.memory,
			});
			globalBaseline = captureGlobalBaseline();
			emit({ type: "ready" });
			return;
		}
		if (message.type === "memory-query") {
			if (options.processModeMemory) {
				const liveBytes = readProcessFootprint();
				if (liveBytes !== undefined) emit({ type: "memory-query-result", requestId: message.requestId, liveBytes, measure: "footprint" });
				return;
			}
			heapProbe ??= createHeapProbe();
			emit({ type: "memory-query-result", requestId: message.requestId, liveBytes: Math.round(heapProbe.estimate()), measure: "heap" });
			return;
		}
		if (message.type === "run") {
			void runCell(message);
			return;
		}
		if (message.type === "tool-reply") {
			if (kernelTools.settleToolReply(message)) return;
			const pending = pendingTools.get(message.callId);
			if (!pending) return;
			pendingTools.delete(message.callId);
			if (message.ok) pending.resolve(message.value);
			else pending.reject(errorFromBridge(message.error));
			return;
		}
		if (message.type === "interrupt") {
			interruptCell(message.reason ?? "interrupted");
			return;
		}
		if (message.type === "close") {
			emit({ type: "closed" });
			transport.close();
		}
	}

	const unsubscribe = transport.onMessage(onMessage);
	return {
		dispose() {
			unsubscribe();
			globalThis.__senpi_restore_console__?.();
		},
	};
}

function durationMs(startedAtMs) {
	return Math.max(0, Math.round(performance.now() - startedAtMs));
}

// senpi#8614: the model keys belong to the cell's invocation, not the kernel's lifetime.
function applyModelEnvironment(modelEnv) {
	let changed = false;
	for (const key of ["PI_MODEL", "PI_PROVIDER", "PI_REASONING_LEVEL"]) {
		if (process.env[key] === modelEnv[key]) continue;
		if (modelEnv[key] === undefined) delete process.env[key];
		else process.env[key] = modelEnv[key];
		changed = true;
	}
	// installShellCapture pins Bun.$ to a copy of the worker environment at startup.
	if (changed) globalThis.Bun?.$?.env?.({ ...process.env });
}

function applySessionEnvironment(sessionEnv) {
	const provided = new Set(Object.keys(sessionEnv ?? {}));
	const deleted = [];
	for (const key of SESSION_ENVIRONMENT_KEYS) {
		if (key in process.env && !provided.has(key)) deleted.push(key);
		delete process.env[key];
	}
	const applied = Object.entries(sessionEnv ?? {});
	for (const [key, value] of applied) process.env[key] = value;
	// A worker's process.env is its own view: Bun.$ and node:child_process read it, but Bun.spawn
	// without an explicit env inherits the OS environ, which also still holds deleted keys because
	// `delete process.env.X` does not unsetenv under Bun. installShellCapture reads these flags and
	// pins the worker's environment view for such children (see worker-shell-capture.js).
	globalThis.__senpi_session_env_deletions__ = deleted;
	globalThis.__senpi_session_env_applied__ = applied.length > 0 || deleted.length > 0;
}

function cellInterruptedError(reason) {
	const error = new Error(`JS cell interrupted: ${reason}`);
	error.name = "CellInterruptedError";
	return error;
}

function bridgeError(error) {
	if (error instanceof Error) {
		return { name: error.name, message: error.message, stack: error.stack, ...(typeof error.code === "string" ? { code: error.code } : {}) };
	}
	return { message: String(error) };
}

function errorFromBridge(error) {
	const result = new Error(error.message);
	if (error.name) result.name = error.name;
	if (error.stack) result.stack = error.stack;
	if (typeof error.code === "string") result.code = error.code;
	if (error.data !== undefined) result.data = error.data;
	return result;
}
