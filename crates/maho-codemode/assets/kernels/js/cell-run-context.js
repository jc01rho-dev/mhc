import { AsyncLocalStorage } from "node:async_hooks";

// The host retires the whole worker on a scoped stop. While it winds down,
// refuse new work from the interrupted cell but allow its cleanup to finish.
const cellRuns = new AsyncLocalStorage();

export function runInCell(cell, run) {
	return cellRuns.run(cell, run);
}

export function runOutsideCell(run) {
	return cellRuns.exit(run);
}

export function currentCell() {
	return cellRuns.getStore();
}

export function releasedCellError() {
	const cell = currentCell();
	return cell?.released === true ? cell.interruption : undefined;
}

export function assertCellLive() {
	const error = releasedCellError();
	if (error !== undefined) throw error;
}

export function onCellRelease(close) {
	const cell = currentCell();
	if (!cell) return () => {};
	cell.onRelease ??= new Set();
	cell.onRelease.add(close);
	return () => cell.onRelease.delete(close);
}

export function releaseCell(cell) {
	cell.released = true;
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
