#!/usr/bin/env bun
// Classified upstream intake (owner decision 2026-12-20). Upstream mhc (Indosaram/mhc) is never merged as a
// branch: every upstream commit is replayed 3-way onto the fork's main on its own (`git merge-tree
// --merge-base=C^`), the same three-way merge `git cherry-pick C` runs, and sorted:
//   clean       applies with no conflict: cherry-pick it with provenance (`git cherry-pick -x`)
//   small       only content conflicts, at most SMALL_HUNKS conflict hunks: cherry-pick it and resolve those hunks
//   large       more hunks, or a file the fork deleted, renamed or never had: re-implement the feature by hand
//   fork-owned  touches the fork's own CI surface or agent docs (FORK_OWNED): never taken from upstream
// Commits a commit-verdict table already judged n/a, already-present or ported, and commits a fork commit
// already cites (`(cherry picked from commit <sha>)`, `up:<sha>`), are skipped.
//
// usage: bun tools/upstream-intake.mjs [--repo DIR] [--target REF] [--upstream REF] [--from REV]
//          [--verdicts TSV]... [--tsv OUT] [--apply BRANCH]
//   --target    fork branch to replay onto (default origin/main)
//   --upstream  upstream branch (default upstream/main)
//   --from      last upstream commit to leave out (default: docs/upstream-compare/intake-from, else the
//               merge-base of --target and --upstream)
//   --verdicts  commit-verdict tables to honor (default: docs/upstream-compare/*-commit-verdicts.tsv)
//   --tsv       also write one row per classified commit
//   --apply     switch the checkout at --repo to a new BRANCH at --target and cherry-pick -x every clean
//               commit in upstream order; the checkout must be clean
import { readdirSync, readFileSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";

export const SMALL_HUNKS = 2;
export const FORK_OWNED = [".github/workflows", "scripts/gh-verify.sh", "scripts/gh-install.sh", "AGENTS.md", "CONTRIBUTING.md"];
const SKIPPED_VERDICTS = new Set(["n/a", "already-present", "ported"]);
const POOL = 8;

export async function git(repo, args, { allowFail = false } = {}) {
	const proc = Bun.spawn(["git", ...args], {
		cwd: repo,
		stdout: "pipe",
		stderr: "pipe",
		env: { ...process.env, GIT_TERMINAL_PROMPT: "0" },
	});
	const [stdout, stderr, code] = await Promise.all([
		new Response(proc.stdout).text(),
		new Response(proc.stderr).text(),
		proc.exited,
	]);
	if (code !== 0 && !allowFail) throw new Error(`git ${args.join(" ")} exited ${code}: ${stderr.trim()}`);
	return { stdout, stderr, code };
}

/** `git merge-tree --write-tree --name-only` output: the result tree, the conflicted paths and the conflict kinds. */
export function parseMergeTree(output) {
	const lines = output.split("\n");
	const blank = lines.indexOf("", 1);
	const files = (blank === -1 ? lines.slice(1) : lines.slice(1, blank)).filter(Boolean);
	const kinds = [...output.matchAll(/^CONFLICT \(([^)]+)\)/gm)].map((match) => match[1]);
	return { tree: lines[0], files, kinds };
}

export function countHunks(text) {
	return text.split("\n").filter((line) => line.startsWith("<<<<<<< ")).length;
}

export function isForkOwned(path) {
	return FORK_OWNED.some((owned) => path === owned || path.startsWith(`${owned}/`));
}

/** `hunks` has one entry per conflicted file: its conflict-marker count, 0 when the file carries none. */
export function classify({ conflicted, kinds, hunks, paths }) {
	if (paths.some(isForkOwned)) return "fork-owned";
	if (!conflicted) return "clean";
	const contentOnly = kinds.length > 0 && kinds.every((kind) => kind === "content") && hunks.every((count) => count > 0);
	return contentOnly && hunks.reduce((sum, count) => sum + count, 0) <= SMALL_HUNKS ? "small" : "large";
}

/** Upstream sha prefixes fork commit messages already cite. */
export function citedShas(log) {
	const cited = new Set();
	for (const match of log.matchAll(/\(cherry picked from commit ([0-9a-f]{40})\)/g)) cited.add(match[1]);
	for (const match of log.matchAll(/\bup:([0-9a-f]{7,40})\b/g)) cited.add(match[1]);
	return cited;
}

/** sha prefix -> verdict for the `mhc` rows of commit-verdict tables (source, sha, date, verdict, ...). */
export function readVerdicts(paths) {
	const verdicts = new Map();
	for (const path of paths) {
		for (const line of readFileSync(path, "utf8").split("\n").slice(1)) {
			const [source, sha, , verdict] = line.split("\t");
			if (source === "mhc" && sha && verdict) verdicts.set(sha, verdict);
		}
	}
	return verdicts;
}

function lookupPrefix(map, sha) {
	for (const [prefix, value] of map) if (sha.startsWith(prefix)) return value;
	return undefined;
}

export function crateOf(path) {
	const parts = path.split("/");
	if (parts[0] !== "crates") return parts[0];
	if (parts[1] === "omo" && parts[2] === "components") return parts[3];
	return ["builtins", "extensions", "vendor", "desktop", "omo"].includes(parts[1]) ? parts[2] : parts[1];
}

async function pool(items, size, task) {
	const results = new Array(items.length);
	let next = 0;
	const worker = async () => {
		while (next < items.length) {
			const index = next++;
			results[index] = await task(items[index]);
		}
	};
	await Promise.all(Array.from({ length: Math.min(size, items.length) }, worker));
	return results;
}

async function replay(repo, target, commit) {
	const merge = await git(repo, ["merge-tree", "--write-tree", "--name-only", `--merge-base=${commit.sha}^`, target, commit.sha], {
		allowFail: true,
	});
	if (merge.code > 1) throw new Error(`merge-tree ${commit.sha} exited ${merge.code}: ${merge.stderr.trim()}`);
	const { tree, files, kinds } = parseMergeTree(merge.stdout);
	const hunks = await Promise.all(
		files.map(async (file) => {
			const blob = await git(repo, ["cat-file", "-p", `${tree}:${file}`], { allowFail: true });
			return blob.code === 0 ? countHunks(blob.stdout) : 0;
		}),
	);
	const changed = await git(repo, ["diff-tree", "--no-commit-id", "--name-only", "-r", "--no-renames", `${commit.sha}^`, commit.sha]);
	const paths = changed.stdout.split("\n").filter(Boolean);
	return {
		...commit,
		class: classify({ conflicted: merge.code === 1, kinds, hunks, paths }),
		hunks: hunks.reduce((sum, count) => sum + count, 0),
		conflicted: files,
		crates: [...new Set(paths.map(crateOf))],
	};
}

/** Classifies every upstream commit in `from..upstream` that no verdict table or fork citation already settles. */
export async function classifyRange({ repo, target, upstream, from, verdictPaths }) {
	const base = from ?? (await git(repo, ["merge-base", target, upstream])).stdout.trim();
	const listed = await git(repo, ["log", "--no-merges", "--reverse", "--format=%H%x09%cs%x09%s", `${base}..${upstream}`]);
	const commits = listed.stdout
		.split("\n")
		.filter(Boolean)
		.map((line) => {
			const [sha, date, ...subject] = line.split("\t");
			return { sha, date, subject: subject.join("\t") };
		});
	const cited = citedShas((await git(repo, ["log", "--format=%B", target])).stdout);
	const verdicts = readVerdicts(verdictPaths);
	const skipped = [];
	const pending = [];
	for (const commit of commits) {
		const citedBy = [...cited].some((prefix) => commit.sha.startsWith(prefix));
		const verdict = lookupPrefix(verdicts, commit.sha);
		if (citedBy) skipped.push({ ...commit, reason: "cited" });
		else if (SKIPPED_VERDICTS.has(verdict)) skipped.push({ ...commit, reason: verdict });
		else pending.push({ ...commit, verdict: verdict ?? "-" });
	}
	const classified = await pool(pending, POOL, (commit) => replay(repo, target, commit));
	return { base, skipped, classified };
}

/** Cherry-picks the clean commits in order onto a new branch; a pick that stops is aborted and reported. */
export async function applyClean({ repo, target, branch, commits }) {
	const status = await git(repo, ["status", "--porcelain"]);
	if (status.stdout.trim()) throw new Error(`${repo} has local changes; --apply needs a clean checkout`);
	await git(repo, ["switch", "-c", branch, target]);
	const outcomes = [];
	for (const commit of commits) {
		const pick = await git(repo, ["cherry-pick", "-x", commit.sha], { allowFail: true });
		if (pick.code === 0) {
			outcomes.push({ sha: commit.sha, outcome: "picked" });
		} else if (/empty/.test(pick.stderr + pick.stdout)) {
			await git(repo, ["cherry-pick", "--skip"]);
			outcomes.push({ sha: commit.sha, outcome: "already-applied" });
		} else {
			await git(repo, ["cherry-pick", "--abort"]);
			outcomes.push({ sha: commit.sha, outcome: "stopped" });
		}
	}
	return outcomes;
}

function parseArgs(argv) {
	const options = { repo: ".", target: "origin/main", upstream: "upstream/main", verdicts: [] };
	for (let index = 0; index < argv.length; index++) {
		const flag = argv[index];
		const value = argv[++index];
		if (value === undefined) throw new Error(`${flag} needs a value`);
		if (flag === "--repo") options.repo = value;
		else if (flag === "--target") options.target = value;
		else if (flag === "--upstream") options.upstream = value;
		else if (flag === "--from") options.from = value;
		else if (flag === "--verdicts") options.verdicts.push(value);
		else if (flag === "--tsv") options.tsv = value;
		else if (flag === "--apply") options.apply = value;
		else throw new Error(`unknown flag ${flag}`);
	}
	return options;
}

function defaultFrom(repo) {
	try {
		return readFileSync(join(repo, "docs", "upstream-compare", "intake-from"), "utf8").trim() || undefined;
	} catch {
		return undefined;
	}
}

function defaultVerdicts(repo) {
	const dir = join(repo, "docs", "upstream-compare");
	try {
		return readdirSync(dir)
			.filter((name) => name.endsWith("-commit-verdicts.tsv"))
			.map((name) => join(dir, name));
	} catch {
		return [];
	}
}

async function main() {
	const options = parseArgs(process.argv.slice(2));
	const repo = resolve(options.repo);
	const verdictPaths = options.verdicts.length > 0 ? options.verdicts : defaultVerdicts(repo);
	const from = options.from ?? defaultFrom(repo);
	const { base, skipped, classified } = await classifyRange({ ...options, repo, from, verdictPaths });
	const byClass = Object.groupBy(classified, (commit) => commit.class);
	console.log(`range ${base.slice(0, 10)}..${options.upstream}: ${skipped.length} skipped, ${classified.length} classified`);
	for (const name of ["clean", "small", "large", "fork-owned"]) {
		const commits = byClass[name] ?? [];
		console.log(`\n${name}: ${commits.length}`);
		for (const commit of commits) {
			const detail = name === "small" ? `  [${commit.conflicted.join(", ")}]` : "";
			console.log(`  ${commit.sha.slice(0, 10)} ${commit.crates.join(",")}  ${commit.subject}${detail}`);
		}
	}
	if (options.tsv) {
		const header = "sha\tdate\tclass\thunks\tconflicted\tcrates\tverdict\tsubject";
		const rows = classified.map((c) =>
			[c.sha, c.date, c.class, c.hunks, c.conflicted.join(","), c.crates.join(","), c.verdict, c.subject].join("\t"),
		);
		writeFileSync(options.tsv, `${[header, ...rows].join("\n")}\n`);
	}
	if (options.apply) {
		const outcomes = await applyClean({ repo, target: options.target, branch: options.apply, commits: byClass.clean ?? [] });
		console.log(`\napplied onto ${options.apply}:`);
		for (const { sha, outcome } of outcomes) console.log(`  ${sha.slice(0, 10)} ${outcome}`);
	}
}

if (import.meta.main) await main();
