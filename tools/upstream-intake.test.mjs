import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
	applyClean,
	citedShas,
	classify,
	classifyRange,
	countHunks,
	crateOf,
	git,
	parseMergeTree,
} from "./upstream-intake.mjs";

describe("pure helpers", () => {
	test("parseMergeTree reads the tree, the conflicted paths and the conflict kinds", () => {
		const output = [
			"4b825dc642cb6eb9a060e54bf8d69288fbee4904",
			"crates/a/src/lib.rs",
			"crates/b/src/gone.rs",
			"",
			"Auto-merging crates/a/src/lib.rs",
			"CONFLICT (content): Merge conflict in crates/a/src/lib.rs",
			"CONFLICT (modify/delete): crates/b/src/gone.rs deleted in X and modified in Y.",
			"",
		].join("\n");
		expect(parseMergeTree(output)).toEqual({
			tree: "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
			files: ["crates/a/src/lib.rs", "crates/b/src/gone.rs"],
			kinds: ["content", "modify/delete"],
		});
		expect(parseMergeTree("4b825dc642cb6eb9a060e54bf8d69288fbee4904\n")).toEqual({
			tree: "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
			files: [],
			kinds: [],
		});
	});

	test("countHunks counts conflict openings only", () => {
		expect(countHunks("a\n<<<<<<< ours\nx\n=======\ny\n>>>>>>> theirs\nb\n<<<<<<< ours\nz\n=======\n>>>>>>> theirs\n")).toBe(2);
		expect(countHunks("no markers\n")).toBe(0);
	});

	test("classify sorts by fork-owned path, conflict and hunk count", () => {
		const base = { conflicted: true, kinds: ["content"], hunks: [1], paths: ["crates/a/src/lib.rs"] };
		expect(classify({ ...base, conflicted: false, kinds: [], hunks: [] })).toBe("clean");
		expect(classify(base)).toBe("small");
		expect(classify({ ...base, kinds: ["content", "content"], hunks: [1, 1] })).toBe("small");
		expect(classify({ ...base, hunks: [3] })).toBe("large");
		expect(classify({ ...base, kinds: ["modify/delete"], hunks: [0] })).toBe("large");
		expect(classify({ ...base, paths: [".github/workflows/ci.yml"], conflicted: false })).toBe("fork-owned");
		expect(classify({ ...base, paths: ["AGENTS.md.bak"], conflicted: false, kinds: [], hunks: [] })).toBe("clean");
	});

	test("citedShas reads cherry-pick trailers and up: citations", () => {
		const sha = "0123456789abcdef0123456789abcdef01234567";
		const cited = citedShas(`port it (up:abc1234)\n\n(cherry picked from commit ${sha})\nsee setup:notahash`);
		expect([...cited].sort()).toEqual([sha, "abc1234"].sort());
	});

	test("crateOf names the crate a path belongs to", () => {
		expect(crateOf("crates/maho-ai/src/lib.rs")).toBe("maho-ai");
		expect(crateOf("crates/builtins/maho-ext-mcp/src/lib.rs")).toBe("maho-ext-mcp");
		expect(crateOf("crates/omo/components/maho-omo-task/src/lib.rs")).toBe("maho-omo-task");
		expect(crateOf("crates/omo/memory-core/src/lib.rs")).toBe("memory-core");
		expect(crateOf("tools/golden/pin.mjs")).toBe("tools");
	});
});

describe("a fork and an upstream that share a root", () => {
	let repo;
	let verdicts;
	const shas = {};

	const write = (path, content) => {
		mkdirSync(join(repo, path, ".."), { recursive: true });
		writeFileSync(join(repo, path), content);
	};
	const commit = async (message) => {
		await git(repo, ["add", "-A"]);
		await git(repo, ["commit", "-q", "-m", message]);
		return (await git(repo, ["rev-parse", "HEAD"])).stdout.trim();
	};
	const lines = (overrides) =>
		Array.from({ length: 10 }, (_, index) => overrides[index + 1] ?? `line${index + 1}`).join("\n") + "\n";

	beforeAll(async () => {
		repo = mkdtempSync(join(tmpdir(), "upstream-intake-"));
		verdicts = join(mkdtempSync(join(tmpdir(), "upstream-intake-verdicts-")), "verdicts.tsv");
		await git(repo, ["init", "-q", "-b", "main"]);
		for (const [key, value] of [["user.name", "t"], ["user.email", "t@example.test"], ["commit.gpgsign", "false"]])
			await git(repo, ["config", key, value]);
		write("a.txt", lines({}));
		write("b.txt", "b\n");
		shas.base = await commit("base");

		await git(repo, ["switch", "-q", "-c", "up"]);
		write("a.txt", lines({ 2: "up2" }));
		shas.clean = await commit("clean change");
		write("a.txt", lines({ 2: "up2", 8: "up8" }));
		shas.small = await commit("small conflict");
		write("b.txt", "b-up\n");
		shas.large = await commit("change a file the fork deleted");
		write(".github/workflows/ci.yml", "on: push\n");
		shas.forkOwned = await commit("touch the CI surface");
		write("d.txt", "d\n");
		shas.cited = await commit("already ported by hand");
		write("e.txt", "e\n");
		shas.judged = await commit("judged n/a");

		await git(repo, ["switch", "-q", "main"]);
		write("a.txt", lines({ 8: "fork8" }));
		rmSync(join(repo, "b.txt"));
		await commit(`fork work (up:${shas.cited.slice(0, 7)})`);

		writeFileSync(
			verdicts,
			`source\tsha\tdate\tverdict\tcrate\tsubject\treason\nmhc\t${shas.judged.slice(0, 10)}\t2026-12-20\tn/a\t-\tjudged n/a\t-\n`,
		);
	});

	afterAll(() => {
		rmSync(repo, { recursive: true, force: true });
		rmSync(join(verdicts, ".."), { recursive: true, force: true });
	});

	test("classifyRange sorts every commit and skips cited and judged ones", async () => {
		const result = await classifyRange({
			repo,
			target: "main",
			upstream: "up",
			verdictPaths: [verdicts],
		});
		expect(result.base).toBe(shas.base);
		expect(result.skipped.map((c) => [c.sha, c.reason])).toEqual([
			[shas.cited, "cited"],
			[shas.judged, "n/a"],
		]);
		expect(result.classified.map((c) => [c.sha, c.class])).toEqual([
			[shas.clean, "clean"],
			[shas.small, "small"],
			[shas.large, "large"],
			[shas.forkOwned, "fork-owned"],
		]);
		const small = result.classified.find((c) => c.sha === shas.small);
		expect([small.hunks, small.conflicted]).toEqual([1, ["a.txt"]]);
	});

	test("applyClean cherry-picks with provenance, and the next run skips the picked commit", async () => {
		const outcomes = await applyClean({ repo, target: "main", branch: "intake", commits: [{ sha: shas.clean }] });
		expect(outcomes).toEqual([{ sha: shas.clean, outcome: "picked" }]);
		const message = (await git(repo, ["log", "-1", "--format=%B"])).stdout;
		expect(message).toContain(`(cherry picked from commit ${shas.clean})`);
		expect((await git(repo, ["show", "HEAD:a.txt"])).stdout).toBe(lines({ 2: "up2", 8: "fork8" }));

		const rerun = await classifyRange({ repo, target: "intake", upstream: "up", from: shas.base, verdictPaths: [] });
		expect(rerun.skipped.map((c) => c.sha)).toContain(shas.clean);
		expect(rerun.classified.map((c) => c.sha)).not.toContain(shas.clean);
	});
});
