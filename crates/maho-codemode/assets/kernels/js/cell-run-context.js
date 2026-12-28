import { AsyncLocalStorage } from "node:async_hooks";

// Every continuation a cell creates (awaits, timers, I/O callbacks) runs inside its cell record. Stopping a cell
// releases it: everything it owns is cleared, rejected or closed (`cell-ownership.js` decides what a cell owns), and
// anything its code tries to start afterwards is refused, while the kernel and its variables stay.
const cellRuns = new AsyncLocalStorage();
const releasedInterruptions = new WeakMap();
const MAX_CAUSE_DEPTH = 8;
const MIN_SWEEP = 1024;

export function runInCell(cell, run) {
	cell.pendingCallbacks = 0;
	cell.continuations = [];
	cell.nextSweep = MIN_SWEEP;
	return cellRuns.run(cell, run);
}

/**
 * Runs `run` with no cell in its async context, so the released-cell guards do not refuse it. Only teardown of what a
 * cell itself acquired belongs here: cleaning up must still work after the cell was stopped.
 */
export function runOutsideCell(run) {
	return cellRuns.exit(run);
}

export function currentCell() {
	return cellRuns.getStore();
}

export function releasedCellError() {
	const cell = cellRuns.getStore();
	return cell?.released === true ? cell.interruption : undefined;
}

export function assertCellLive() {
	const error = releasedCellError();
	if (error !== undefined) throw error;
}

export function onCellRelease(close) {
	const cell = cellRuns.getStore();
	return cell === undefined ? () => {} : onReleaseOf(cell, close);
}

export function onReleaseOf(cell, close) {
	cell.onRelease ??= new Set();
	cell.onRelease.add(close);
	return () => cell.onRelease.delete(close);
}

/**
 * Releases the cell: every closer runs even when an earlier one throws, and the failures are returned so the caller
 * can report them; a resource that would not close is a fact the user should see, not something to swallow.
 */
export function releaseCell(cell) {
	cell.released = true;
	releasedInterruptions.set(cell.interruption, cell);
	const failures = [];
	for (const close of cell.onRelease ?? []) {
		try {
			close();
		} catch (error) {
			failures.push(error);
		}
	}
	cell.onRelease?.clear();
	return failures;
}

/**
 * The cell an unhandled rejection came from: a released cell whose interruption is the reason or sits in its `cause`
 * chain, or the cell whose async context the rejection runs in (Node exposes it to the handler; Bun does not).
 */
export function cellOfRejection(reason) {
	let current = reason;
	for (let depth = 0; depth < MAX_CAUSE_DEPTH && typeof current === "object" && current !== null; depth++) {
		const cell = releasedInterruptions.get(current);
		if (cell !== undefined) return cell;
		current = current.cause;
	}
	return cellRuns.getStore();
}

const nativeThen = Promise.prototype.then;

function pending(ref) {
	const chain = ref.deref();
	return chain !== undefined && Bun.peek.status(chain) === "pending";
}

// An async callback can outlive its reaction. For a plain thenable, observe the
// adopting chain instead of reading .then a second time or consuming a rejection.
function trackAsyncResult(cell, result, chain) {
	if (result === null || (typeof result !== "object" && typeof result !== "function")) return;
	const work = Bun.peek.status(result) === "pending" ? result : chain;
	if (Bun.peek.status(work) !== "pending") return;
	cell.continuations.push(new WeakRef(work));
	// Amortize pruning across long runs, including batches of mostly pending work.
	if (cell.continuations.length >= cell.nextSweep) {
		cell.continuations = cell.continuations.filter(pending);
		cell.nextSweep = Math.max(MIN_SWEEP, cell.continuations.length * 2);
	}
}

function ignore() {}

// Async functions and I/O bypass the cell's Promise constructor. Count reactions
// at attachment, not via the chain returned by then (species can return any object).
const scopedThen = new Proxy(nativeThen, {
	apply(target, promise, args) {
		const cell = currentCell();
		// A late resource can still carry the stopped run's context after finish.
		if (!cell?.continuations) return Reflect.apply(target, promise, cell?.released ? [ignore, ignore] : args);
		const react = (callback, rejected) => value => {
			cell.pendingCallbacks--;
			if (cell.released && !cell.continuations) return;
			if (typeof callback !== "function") {
				if (rejected) throw value;
				return value;
			}
			const result = callback(value);
			if (cell.continuations) trackAsyncResult(cell, result, chain);
			return result;
		};
		const chain = Reflect.apply(target, promise, [react(args[0], false), react(args[1], true)]);
		cell.pendingCallbacks++;
		return chain;
	},
});

export function setCellPromiseTracking(enabled) {
	Promise.prototype.then = enabled ? scopedThen : nativeThen;
}

export function hasPendingContinuation(cell) {
	return cell.pendingCallbacks > 0 || cell.continuations.some(pending);
}

// Only new Promise and Promise.withResolvers create a resolver pair owned by the cell.
const nativeMethods = new Map();
for (const name of ["resolve", "reject", "try"]) {
	const method = Promise[name]?.bind(Promise);
	if (method) nativeMethods.set(name, method);
}

// A combinator can settle before its inputs. Track the actual input (including a .then chain
// on an earlier cell's promise), without iterating twice or assimilating a thenable twice.
function* trackInputs(cell, inputs) {
	const settled = () => { cell.pendingInputs--; };
	for (const input of inputs) {
		const promise = Promise.resolve(input);
		cell.pendingInputs++;
		nativeThen.call(promise, settled, settled);
		yield promise;
	}
}

for (const name of ["all", "allSettled", "race", "any"]) {
	const combine = Promise[name].bind(Promise);
	nativeMethods.set(name, inputs => {
		const cell = currentCell();
		return combine(cell ? trackInputs(cell, inputs) : inputs);
	});
}

// Interrupt the actual promise the cell created, not the runtime's wait for the whole cell. A saved
// resolver then cannot wake the old await. Leave the worker's own Promise and cleanup code alone.
export const cellPromise = new Proxy(Promise, {
	get(target, key, receiver) {
		if (receiver === cellPromise && nativeMethods.has(key)) return nativeMethods.get(key);
		return Reflect.get(target, key, receiver);
	},
	construct(target, args, newTarget) {
		const cell = currentCell();
		const [executor] = args;
		if (!cell || newTarget !== cellPromise || typeof executor !== "function") return Reflect.construct(target, args, newTarget);
		assertCellLive();
		const promise = new target((resolve, reject) => {
			const forget = onReleaseOf(cell, () => {
				// The cell may have created a promise without ever awaiting it.
				promise.catch(() => {});
				reject(cell.interruption);
			});
			try {
				executor(value => { forget(); resolve(value); }, error => { forget(); reject(error); });
			} catch (error) {
				forget();
				throw error;
			}
		});
		return promise;
	},
});

// Check at the write, after evaluation of a possibly asynchronous RHS. This covers the generated
// globalThis targets (including destructuring and defaults) and explicit writes in catch/finally.
export const cellGlobals = new Proxy(globalThis, {
	get(target, key, receiver) {
		const value = Reflect.get(target, key);
		if (value === target) return receiver;
		return value === Promise ? cellPromise : value;
	},
	set(target, key, value) {
		assertCellLive();
		return Reflect.set(target, key, value);
	},
	defineProperty(target, key, descriptor) {
		assertCellLive();
		return Reflect.defineProperty(target, key, descriptor);
	},
	deleteProperty(target, key) {
		assertCellLive();
		return Reflect.deleteProperty(target, key);
	},
});
