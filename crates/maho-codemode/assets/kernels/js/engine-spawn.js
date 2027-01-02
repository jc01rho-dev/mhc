// senpi#2881: the process-table reads that retire a cell's tree are the engine's own subprocesses, not the cell's.
// Spawned through the cell-capturing Bun.spawn while the cell was still active, they used to be recorded as its
// children, so the stop's own release killed them mid-read: both kill legs then saw an empty table and the cell's forked
// grandchild escaped. A spawn started inside `spawnAsEngine` is never tracked or refused as a cell's (the call is
// synchronous, so a depth counter suffices).
let engineSpawnDepth = 0;

export function isEngineSpawn() {
	return engineSpawnDepth > 0;
}

export function spawnAsEngine(spawn) {
	engineSpawnDepth += 1;
	try {
		return spawn();
	} finally {
		engineSpawnDepth -= 1;
	}
}
