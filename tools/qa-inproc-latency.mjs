#!/usr/bin/env bun
// Installed-session nested tool-call latency probe (port of senpi#8075 scripts/qa-inproc-latency.ts).
//
// Load it inside a JavaScript eval cell of an installed mhc session and pass the cell's real bindings:
//   const { probeInProcess } = await import("/abs/path/tools/qa-inproc-latency.mjs");
//   return await probeInProcess("read", tool, tool_schema, "<installed mhc --version>");
// Use one cell per row (bridge, todo, read, read-missing, grep, glob, bash, write), sequentially: each
// cell discards 20 warm-ups and times 200 calls, so its 220 nested calls stay within the nested-call
// record limit of 256. `bridge` times a schema lookup, not a tool execution. A refused call or a failed
// positive control throws instead of being timed as a successful read or write. Report rows whose
// starting/ending one-minute load is outside the load budget separately.
//
//   bun tools/qa-inproc-latency.mjs --self-test
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { loadavg, tmpdir } from "node:os";
import { join } from "node:path";

export const PROBE_ROWS = ["bridge", "todo", "read", "read-missing", "grep", "glob", "bash", "write"];

/** Discards 20 warm-up calls, then reports nearest-rank minimum/p50/p95 over 200 timed calls. */
export async function sampleLatency(call, now = () => performance.now()) {
	for (let n = 0; n < 20; n++) await call();
	const times = [];
	for (let n = 0; n < 200; n++) {
		const start = now();
		await call();
		times.push(now() - start);
	}
	times.sort((a, b) => a - b);
	return { samples: times.length, minMs: times[0], p50Ms: times[99], p95Ms: times[189] };
}

/** Times one probe row through the cell's real `tool` and `tool_schema` bindings; no model or mock tools. */
export async function probeInProcess(row, tool, schema, version) {
	if (!PROBE_ROWS.includes(row)) throw new RangeError(`Unknown probe row: ${row}`);
	const dir = await mkdtemp(join(tmpdir(), "codemode-probe-"));
	try {
		const file = join(dir, "three.txt");
		await writeFile(file, "first\nneedle\nlast\n");
		const checked = async (name, args, needle, expectError = false) => {
			const result = await tool[name](args);
			if (
				(result.hasError === true) !== expectError ||
				(needle && !result.text.includes(needle)) ||
				(expectError && !/ENOENT|not found|no such file|does not exist/i.test(result.text))
			)
				throw new Error(`Unexpected ${row} result; refusing to time the wrong path`);
		};
		const calls = {
			bridge: () => schema("read"),
			todo: () => checked("todo", { op: "view" }),
			read: () => checked("read", { path: file }, "needle"),
			"read-missing": () => checked("read", { path: join(dir, "absent.txt") }, "absent.txt", true),
			grep: () => checked("grep", { path: dir, pattern: "needle" }, "three.txt"),
			glob: () => checked("glob", { path: dir, pattern: "*.txt" }, "three.txt"),
			bash: () => checked("bash", { command: "true" }),
			write: () => checked("write", { path: join(dir, "output.txt"), content: "probe\n" }),
		};
		const startLoad = loadavg()[0];
		const summary = await sampleLatency(calls[row]);
		return { row, version, runtime: process.versions.bun ?? process.version, startLoad, endLoad: loadavg()[0], ...summary };
	} finally {
		await rm(dir, { recursive: true, force: true });
	}
}

/** Upstream test/bench/inproc-latency.test.ts contracts, runnable without an installed session. */
async function selfTest() {
	const failures = [];
	let checks = 0;
	const check = (name, ok) => {
		checks++;
		if (!ok) failures.push(name);
	};

	// A missing tool reply is not the expected missing-file result: the row refuses to time it.
	const missingTool = { read: async () => ({ text: "Tool read not found", hasError: true }) };
	const refused = await probeInProcess("read-missing", missingTool, async () => ({}), "fixture").then(
		() => undefined,
		(error) => error,
	);
	check("missing tool is refused", refused instanceof Error && refused.message.includes("Unexpected read-missing"));

	// Twenty warm-ups are dropped and percentiles are nearest-rank over two hundred calls.
	let clock = 0;
	let calls = 0;
	const result = await sampleLatency(
		async () => {
			calls++;
			clock += calls <= 20 ? 10_000 : calls - 20;
		},
		() => clock,
	);
	check(
		"nearest-rank percentiles",
		JSON.stringify(result) === JSON.stringify({ samples: 200, minMs: 1, p50Ms: 100, p95Ms: 190 }),
	);
	check("220 calls", calls === 220);

	// A real read of the probe fixture is timed and reported with the row's identity.
	const reads = { read: async ({ path }) => ({ text: `${path}\nneedle`, hasError: false }) };
	const timed = await probeInProcess("read", reads, async () => ({}), "fixture");
	check("read row reports 200 samples", timed.row === "read" && timed.version === "fixture" && timed.samples === 200);

	if (failures.length > 0) {
		console.error(`self-test failed: ${failures.join(", ")}`);
		return 1;
	}
	console.log(`self-test: ${checks}/${checks} passed`);
	return 0;
}

if (import.meta.main) {
	const [arg] = process.argv.slice(2);
	if (arg !== "--self-test") {
		console.error("usage: bun tools/qa-inproc-latency.mjs --self-test (load probeInProcess inside an eval cell to measure)");
		process.exit(2);
	}
	process.exit(await selfTest());
}
